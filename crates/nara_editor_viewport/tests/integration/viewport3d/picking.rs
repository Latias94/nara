use nara_core::{Aabb3d, Affine3A, EntityUuid, Quat, Ray3d, Vec2, Vec3};
use nara_editor_viewport::viewport3d::{
    PanelPoint, PanelSize, PickCandidate3D, ViewportCamera3D, ViewportProjection3D, pick_box_3d,
    pick_ray_3d,
};

fn id(suffix: u8) -> EntityUuid {
    format!("11111111-1111-4111-8111-{suffix:012}")
        .parse()
        .unwrap()
}

fn point(x: f32, y: f32) -> PanelPoint {
    PanelPoint(Vec2::new(x, y))
}

fn camera(projection: ViewportProjection3D) -> ViewportCamera3D {
    ViewportCamera3D::new(
        PanelSize::new(200.0, 200.0).unwrap(),
        Vec3::ZERO,
        Vec3::NEG_Z,
        projection,
    )
    .unwrap()
}

fn aabb(id: u8, min: Vec3, max: Vec3) -> PickCandidate3D {
    PickCandidate3D::from_world_aabb(self::id(id), Aabb3d::new(min, max).unwrap())
}

fn rotated_bounds(id: u8) -> PickCandidate3D {
    let extent = Vec3::new(1.0, 0.1, 0.2);
    let bounds = Aabb3d::new(-extent, extent).unwrap();
    let world = Affine3A::from_scale_rotation_translation(
        Vec3::new(2.0, -1.0, 3.0),
        Quat::from_rotation_z(std::f32::consts::FRAC_PI_4),
        Vec3::NEG_Z * 8.0,
    );
    PickCandidate3D::new(self::id(id), bounds, world).unwrap()
}

#[test]
fn ray_picks_nearest_then_lowest_uuid() {
    let ray = Ray3d::new(Vec3::ZERO, Vec3::NEG_Z).unwrap();
    let bounds = |id, z| aabb(id, Vec3::new(-1.0, -1.0, z - 1.0), Vec3::new(1.0, 1.0, z));
    let candidates = [bounds(4, -8.0), bounds(3, -2.0), bounds(2, -2.0)];
    for order in [
        &candidates,
        &[
            candidates[2].clone(),
            candidates[0].clone(),
            candidates[1].clone(),
        ],
    ] {
        let hit = pick_ray_3d(ray, order).unwrap();
        assert_eq!(hit.entity, id(2));
        assert_eq!(hit.distance, 2.0);
        assert_eq!(hit.position, Vec3::NEG_Z * 2.0);
    }
}

#[test]
fn ray_distance_and_position_share_the_same_double_precision_direction() {
    let ray = Ray3d::new(Vec3::ZERO, Vec3::new(0.6, 0.8, 0.0)).unwrap();
    let target = aabb(1, Vec3::new(3.75, 4.0, -1.0), Vec3::new(4.0, 6.0, 1.0));
    let hit = pick_ray_3d(ray, &[target]).unwrap();
    assert_eq!(hit.distance, 6.25);
    assert_eq!(hit.position, Vec3::new(3.75, 5.0, 0.0));
}

#[test]
fn ray_handles_inside_hits_parallel_slabs_and_boxes_behind_it() {
    let ray = Ray3d::new(Vec3::Y, Vec3::X).unwrap();
    let outside = aabb(1, Vec3::new(1.0, -1.0, -1.0), Vec3::new(3.0, 0.9, 1.0));
    let behind = aabb(2, Vec3::new(-3.0, -1.0, -1.0), Vec3::new(-1.0, 1.0, 1.0));
    assert_eq!(pick_ray_3d(ray, &[outside, behind]), None);
    let tangent = aabb(3, Vec3::new(1.0, -1.0, -1.0), Vec3::new(3.0, 1.0, 1.0));
    assert_eq!(
        pick_ray_3d(ray, std::slice::from_ref(&tangent))
            .unwrap()
            .distance,
        1.0
    );
    let inside = aabb(4, -Vec3::ONE, Vec3::ONE);
    let hit = pick_ray_3d(ray, &[tangent, inside]).unwrap();
    assert_eq!(hit.entity, id(4));
    assert_eq!(hit.distance, 0.0);
    assert_eq!(hit.position, ray.origin());
}

#[test]
fn rotated_reflected_boxes_use_local_slabs_and_world_distances() {
    let bounds = [rotated_bounds(1)];
    let hit = Ray3d::new(Vec3::new(0.7, 0.7, 0.0), Vec3::NEG_Z).unwrap();
    let miss = Ray3d::new(Vec3::new(0.7, -0.7, 0.0), Vec3::NEG_Z).unwrap();
    let hit = pick_ray_3d(hit, &bounds).unwrap();
    assert!((hit.distance - 7.4).abs() < 1e-6);
    assert!(hit.position.abs_diff_eq(Vec3::new(0.7, 0.7, -7.4), 1e-6));
    assert_eq!(pick_ray_3d(miss, &bounds), None);
    assert!(
        PickCandidate3D::new(
            id(2),
            Aabb3d::new(-Vec3::ONE, Vec3::ONE).unwrap(),
            Affine3A::from_scale(Vec3::new(1.0, 0.0, 1.0)),
        )
        .is_none()
    );
}

#[test]
fn marquee_detects_silhouette_intersection_without_corner_containment() {
    let camera = camera(ViewportProjection3D::Orthographic {
        vertical_size: 4.0,
        near: 0.0,
        far: 20.0,
    });
    let candidates = [rotated_bounds(1)];
    // Each corner of this marquee is outside the narrow diagonal shape.
    assert_eq!(
        pick_box_3d(camera, point(20.0, 92.0), point(180.0, 108.0), &candidates),
        [id(1)]
    );
    // This marquee is inside the screen AABB but outside the projected box.
    assert!(
        pick_box_3d(
            camera,
            point(129.0, 129.0),
            point(140.0, 140.0),
            &candidates
        )
        .is_empty()
    );
}

#[test]
fn marquee_only_hits_a_collinear_projection_where_the_segment_intersects() {
    let camera = camera(ViewportProjection3D::Orthographic {
        vertical_size: 4.0,
        near: 0.0,
        far: 20.0,
    });
    let bounds = Aabb3d::new(Vec3::NEG_X, Vec3::X).unwrap();
    let world = Affine3A::from_rotation_translation(
        Quat::from_rotation_z(std::f32::consts::FRAC_PI_4),
        Vec3::NEG_Z * 8.0,
    );
    let candidates = [PickCandidate3D::new(id(1), bounds, world).unwrap()];
    assert!(
        pick_box_3d(
            camera,
            point(110.0, 110.0),
            point(125.0, 125.0),
            &candidates
        )
        .is_empty()
    );
    assert_eq!(
        pick_box_3d(camera, point(110.0, 87.0), point(113.0, 89.0), &candidates),
        [id(1)]
    );
}

#[test]
fn marquee_only_hits_duplicate_projected_vertices_when_the_point_touches() {
    let camera = camera(ViewportProjection3D::Orthographic {
        vertical_size: 4.0,
        near: 0.0,
        far: 20.0,
    });
    let candidates = [aabb(1, Vec3::NEG_Z * 9.0, Vec3::NEG_Z * 2.0)];
    assert!(
        pick_box_3d(
            camera,
            point(100.5, 100.0),
            point(108.0, 108.0),
            &candidates
        )
        .is_empty()
    );
    assert_eq!(
        pick_box_3d(
            camera,
            point(100.0, 100.0),
            point(100.0, 100.0),
            &candidates
        ),
        [id(1)]
    );
}

#[test]
fn perspective_marquee_clips_crossing_boxes_and_excludes_behind_camera() {
    let camera = camera(ViewportProjection3D::Perspective {
        fov_y_radians: std::f32::consts::FRAC_PI_2,
        near: 0.5,
    });
    let candidates = [
        aabb(3, Vec3::new(0.2, -0.1, -2.0), Vec3::new(0.25, 0.1, 1.0)),
        aabb(1, Vec3::new(0.2, -0.1, 0.1), Vec3::new(0.25, 0.1, 1.0)),
        aabb(2, Vec3::new(0.2, -0.1, -0.4), Vec3::new(0.25, 0.1, -0.1)),
    ];
    // The far corners project near x=110. Only the clipped part reaches x=139.
    assert_eq!(
        pick_box_3d(camera, point(139.0, 102.0), point(142.0, 98.0), &candidates),
        [id(3)]
    );
}

#[test]
fn orthographic_marquee_clips_both_depth_planes_and_sorts_unique_hits() {
    let camera = camera(ViewportProjection3D::Orthographic {
        vertical_size: 4.0,
        near: 1.0,
        far: 3.0,
    });
    let spanning = aabb(4, Vec3::new(-0.2, -0.2, -5.0), Vec3::new(0.2, 0.2, 0.0));
    let candidates = [
        spanning.clone(),
        aabb(2, Vec3::NEG_Z * 2.0, Vec3::NEG_Z * 2.0),
        aabb(1, Vec3::new(-0.2, -0.2, -5.0), Vec3::new(0.2, 0.2, -3.1)),
        spanning,
    ];
    assert_eq!(
        pick_box_3d(camera, point(111.0, 111.0), point(89.0, 89.0), &candidates),
        [id(2), id(4)]
    );
    assert!(pick_box_3d(camera, point(-40.0, 0.0), point(-10.0, 200.0), &candidates).is_empty());
    assert!(
        pick_box_3d(
            camera,
            point(f32::NAN, 0.0),
            point(200.0, 200.0),
            &candidates
        )
        .is_empty()
    );
}

#[test]
fn hollow_frame_is_transparent_to_the_center_ray() {
    let mut triangles = Vec::new();
    for [x0, x1, y0, y1] in [
        [-2., -1., -2., 2.],
        [1., 2., -2., 2.],
        [-1., 1., 1., 2.],
        [-1., 1., -2., -1.],
    ] {
        let [a, b, c, d] =
            [(x0, y0), (x1, y0), (x1, y1), (x0, y1)].map(|(x, y)| Vec3::new(x, y, -2.));
        triangles.extend([[a, b, c], [a, c, d]]);
    }
    let frame = aabb(1, Vec3::new(-2., -2., -2.), Vec3::new(2., 2., -2.)).with_triangles(triangles);
    let rear = aabb(2, Vec3::new(-2., -2., -6.), Vec3::new(2., 2., -5.));
    let candidates = [frame, rear];
    for (x, expected, distance) in [(0., 2, 5.), (1.5, 1, 2.)] {
        let hit = pick_ray_3d(Ray3d::new(Vec3::X * x, Vec3::NEG_Z).unwrap(), &candidates).unwrap();
        assert_eq!(hit.entity, id(expected));
        assert_eq!(hit.distance, distance);
        assert_eq!(hit.normal, Vec3::Z);
    }
}

#[test]
fn camera_rays_and_placement_share_the_elevated_ramp_surface() {
    use nara_editor_viewport::viewport3d::{PlacementPreview3D, PlacementSurface3D};
    let target = Vec3::Y * 3.;
    let triangle = [
        Vec3::new(-1., -1., -1.),
        Vec3::new(0., 0., 1.),
        Vec3::new(1., 1., -1.),
    ];
    let world =
        Affine3A::from_scale_rotation_translation(Vec3::new(2., 1., 3.), Quat::IDENTITY, target);
    let ramp = PickCandidate3D::new(id(1), Aabb3d::new(-Vec3::ONE, Vec3::ONE).unwrap(), world)
        .unwrap()
        .with_triangles(vec![triangle]);
    let normal = Vec3::new(-1., 2., 0.).normalize();
    let center = point(100., 100.);
    for projection in [
        ViewportProjection3D::Perspective {
            fov_y_radians: 1.,
            near: 0.5,
        },
        ViewportProjection3D::Orthographic {
            vertical_size: 6.,
            near: 0.5,
            far: 30.,
        },
    ] {
        let camera = ViewportCamera3D::new(
            PanelSize::new(200., 200.).unwrap(),
            target + Vec3::new(0., 6., 8.),
            target,
            projection,
        )
        .unwrap();
        let hit = camera.pick(center, std::slice::from_ref(&ramp)).unwrap();
        assert!((hit.distance - 9.5).abs() < 1e-5);
        assert!(hit.position.abs_diff_eq(target, 1e-5));
        assert!(hit.normal.abs_diff_eq(normal, 1e-5));
        let surface = PlacementSurface3D {
            point: hit.position,
            normal: hit.normal,
        };
        let placement = PlacementPreview3D::project(camera, center, Some(surface), None).unwrap();
        assert!(placement.position().abs_diff_eq(target, 1e-5));
        assert!((placement.transform().rotation * Vec3::Y).abs_diff_eq(normal, 1e-5));
        assert_eq!(
            PlacementPreview3D::project(camera, center, None, None)
                .unwrap()
                .position()
                .y,
            0.
        );
    }
}
